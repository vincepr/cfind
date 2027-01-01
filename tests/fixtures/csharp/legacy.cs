// The style of older code: no generics, brackets on the same line, comments everywhere.
using System;
using System.Collections;
namespace Legacy.Business {
	/// <summary>
	///		Summary description for <c>Order</c>.
	/// </summary>
	public class OrderForm : System.Windows.Forms.Form {
		private System.ComponentModel.IContainer components = null;
		private DataSet data = new DataSet();

		public OrderForm () {
			InitializeComponent ();
			this.button1.Click += new System.EventHandler (this.button1_Click);
		}

		#region Windows Form Designer generated code
		private void InitializeComponent()
		{
			this.components = new System.ComponentModel.Container();
			this.button1.Size = new System.Drawing.Size(75, 23);
			this.Text = "Don't {close";
		}
		#endregion

		protected override void Dispose (bool disposing) {
			if (disposing && (components != null)) {
				components.Dispose();
			}
			base.Dispose (disposing);
		}

		public int Count { get { lock (this) { return count; } } set { count = value; } }
		public static OrderForm Create (string connection) { return new OrderForm (); }

		//public void CommentedOut() {
		private void button1_Click(object sender, System.EventArgs e) { /* nothing */ }
	};
	public enum Kind { A, B };
}
